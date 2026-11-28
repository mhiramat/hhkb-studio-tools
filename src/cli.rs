#[cfg(target_os = "linux")]
use std::ffi::OsStr;
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
#[cfg(unix)]
use std::os::unix::fs::FileTypeExt as _;
#[cfg(target_os = "linux")]
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::{cmp, fs, io, str};

use anyhow::Context as _;
use bstr::BStr;
use clap::Parser as _;
use tracing_subscriber::prelude::*;

use crate::keymap::{LAYER_DATA_LEN, PROFILE_DATA_LEN};
use crate::{keymap, layout, scancode};

#[cfg(any(target_os = "linux", test))]
const PFU_VENDOR_ID: u16 = 0x04fe;
const HHKB_STUDIO_NAME_PREFIX: &str = "HHKB-Studio";
const PROFILE_COUNT: u16 = 4;
const MAX_PROFILE_INPUT_LEN: usize = 1024 * 1024;

const GET_PRODUCT_NAME: u16 = 0x1001;
const GET_KEYBOARD_LAYOUT: u16 = 0x1002;
const GET_BOOT_LOADER_VERSION: u16 = 0x1003; // ?
const GET_MODEL_NAME: u16 = 0x1005;
const GET_SERIAL_NUMBER: u16 = 0x1007;
const GET_FIRMWARE_VERSION: u16 = 0x100b;

const GET_DIPSW: u16 = 0x1103;

const GET_CURRENT_PROFILE: u16 = 0x1101;
const SET_CURRENT_PROFILE: u16 = 0x1101;

#[derive(Clone, Debug, clap::Parser)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Clone, Debug, clap::Subcommand)]
enum Command {
    Info(InfoArgs),
    ReadProfile(ReadProfileArgs),
    WriteProfile(WriteProfileArgs),
    ShowProfile(ShowProfileArgs),
}

#[derive(Clone, Debug, clap::Args)]
struct ConnectionArgs {
    /// Path to device file to communicate over
    #[arg(long, default_value = "/dev/hidraw1")]
    device: PathBuf,
}

pub fn run() -> anyhow::Result<()> {
    tracing_subscriber::registry()
        .with(tracing_subscriber::fmt::layer().with_writer(io::stderr))
        .with(tracing_subscriber::EnvFilter::from_default_env())
        .init();
    let cli = Cli::parse();
    match &cli.command {
        Command::Info(args) => run_info(args),
        Command::ReadProfile(args) => run_read_profile(args),
        Command::WriteProfile(args) => run_write_profile(args),
        Command::ShowProfile(args) => run_show_profile(args),
    }
}

/// Print information about the connected keyboard
#[derive(Clone, Debug, clap::Args)]
struct InfoArgs {
    #[command(flatten)]
    connection: ConnectionArgs,
    /// Show fetched data without interpreting
    #[arg(long)]
    raw: bool,
}

fn run_info(args: &InfoArgs) -> anyhow::Result<()> {
    let mut dev = open_device(&args.connection)?;
    if args.raw {
        for code in 0x1000..0x1010 {
            let message = get_simple(&mut dev, code)?;
            println!("{code:04x}: {:?}", &BStr::new(&message[3..]));
        }
    } else {
        let message = get_simple(&mut dev, GET_PRODUCT_NAME)?;
        println!("Product name: {}", sanitize_device_str(&message[3..]));
        let message = get_simple(&mut dev, GET_MODEL_NAME)?;
        println!("Model name: {}", sanitize_device_str(&message[3..]));
        let message = get_simple(&mut dev, GET_SERIAL_NUMBER)?;
        println!("Serial number: {}", sanitize_device_str(&message[3..]));
        let message = get_simple(&mut dev, GET_KEYBOARD_LAYOUT)?;
        println!("Keyboard layout: {}", sanitize_device_str(&message[3..]));
        let message = get_simple(&mut dev, GET_BOOT_LOADER_VERSION)?;
        println!(
            "Boot loader version?: {}",
            sanitize_device_str(&message[3..])
        );
        let message = get_simple(&mut dev, GET_FIRMWARE_VERSION)?;
        println!("Firmware version: {}", sanitize_device_str(&message[3..]));

        let message = get_simple(&mut dev, GET_DIPSW)?;
        println!("DIP Sw: {:06b}", pack_dipsw(&message[3..9]));
        let index = get_current_profile(&mut dev)?;
        println!("Current profile: {index}");
    }
    Ok(())
}

/// Fetch keymap profile and save to file
#[derive(Clone, Debug, clap::Args)]
struct ReadProfileArgs {
    #[command(flatten)]
    connection: ConnectionArgs,
    /// Output file [default: stdout]
    #[arg(short, long)]
    output: Option<PathBuf>,
    /// Output raw binary data
    #[arg(long)]
    raw: bool,
    /// Profile index to fetch [default: current profile]
    #[arg(long, value_parser = clap::value_parser!(u16).range(0..4))]
    index: Option<u16>,
}

fn run_read_profile(args: &ReadProfileArgs) -> anyhow::Result<()> {
    let mut dev = open_device(&args.connection)?;
    if args.index.is_some() {
        verify_product_name(&mut dev)?;
    }
    let data = maybe_switch_profile(&mut dev, args.index, |dev| {
        read_data(dev, 0, PROFILE_DATA_LEN.try_into().unwrap())
    })?;
    let serialized = if args.raw {
        data
    } else {
        keymap::serialize_to_toml_string(&data).into_bytes()
    };
    if let Some(path) = &args.output {
        fs::write(path, serialized)
            .with_context(|| format!("failed to write {}", path.display()))?;
    } else {
        io::stdout().write_all(&serialized)?;
    }
    Ok(())
}

/// Load keymap profile from file
#[derive(Clone, Debug, clap::Args)]
struct WriteProfileArgs {
    #[command(flatten)]
    connection: ConnectionArgs,
    /// Input file [default: stdin]
    #[arg(short, long)]
    input: Option<PathBuf>,
    /// Profile index to write [default: current profile]
    #[arg(long, value_parser = clap::value_parser!(u16).range(0..4))]
    index: Option<u16>,
}

fn run_write_profile(args: &WriteProfileArgs) -> anyhow::Result<()> {
    let data = read_profile_data(args.input.as_deref())?;
    let mut dev = open_device(&args.connection)?;
    verify_product_name(&mut dev)?;
    maybe_switch_profile(&mut dev, args.index, |dev| write_data(dev, 0, &data))?;
    Ok(())
}

/// Show keymap profile data
#[derive(Clone, Debug, clap::Args)]
struct ShowProfileArgs {
    /// Input file [default: stdin]
    #[arg(short, long)]
    input: Option<PathBuf>,
    /// Print each row ignoring physical layout
    #[arg(long)]
    no_layout: bool,
}

fn run_show_profile(args: &ShowProfileArgs) -> anyhow::Result<()> {
    let profile_data = read_profile_data(args.input.as_deref())?;
    for (i, data) in profile_data.chunks_exact(LAYER_DATA_LEN).enumerate() {
        println!("Layer #{i}");
        let scancodes: Vec<_> = data
            .chunks_exact(2)
            .map(|d| u16::from_be_bytes(d.try_into().unwrap()))
            .collect();
        if args.no_layout {
            for codes in scancodes.chunks(15) {
                println!("  {codes:04x?}");
            }
        } else {
            let widths_map = &layout::US_LAYOUT_WIDTHS_MAP;
            for (codes, widths) in scancodes.chunks(15).zip(widths_map) {
                let formatted_codes =
                    layout::format_row(widths, codes.iter().map(|n| format!("{n:04x}")));
                let formatted_labels = layout::format_row(
                    widths,
                    codes
                        .iter()
                        .map(|n| scancode::scancode_to_label(*n).unwrap_or("")),
                );
                println!("  {formatted_codes}");
                println!("  {formatted_labels}");
            }
        }
    }
    Ok(())
}

fn read_profile_data(maybe_path: Option<&Path>) -> anyhow::Result<Vec<u8>> {
    let data = if let Some(path) = maybe_path {
        let file =
            File::open(path).with_context(|| format!("failed to open {}", path.display()))?;
        read_bounded(file, MAX_PROFILE_INPUT_LEN)
            .with_context(|| format!("failed to read {}", path.display()))?
    } else {
        read_bounded(io::stdin(), MAX_PROFILE_INPUT_LEN)?
    };
    if data.contains(&b'\0') {
        anyhow::ensure!(
            data.len() == PROFILE_DATA_LEN,
            "unexpected profile data length"
        );
        Ok(data)
    } else {
        let serialized = str::from_utf8(&data).context("invalid profile text")?;
        keymap::parse_toml_string(serialized)
    }
}

fn read_bounded<R: Read>(reader: R, max_len: usize) -> anyhow::Result<Vec<u8>> {
    let mut buf = Vec::with_capacity(cmp::min(PROFILE_DATA_LEN, max_len));
    let limit = u64::try_from(max_len)
        .ok()
        .and_then(|n| n.checked_add(1))
        .unwrap_or(u64::MAX);
    reader.take(limit).read_to_end(&mut buf)?;
    anyhow::ensure!(
        buf.len() <= max_len,
        "profile input exceeds maximum allowed size ({max_len} bytes)"
    );
    Ok(buf)
}

fn maybe_switch_profile<D: Read + Write, O>(
    dev: &mut D,
    profile_index: Option<u16>,
    f: impl FnOnce(&mut D) -> io::Result<O>,
) -> io::Result<O> {
    let old_profile_index = if let Some(index) = profile_index {
        let old_index = get_current_profile(dev)?;
        if old_index >= PROFILE_COUNT {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unexpected current profile index: {old_index}"),
            ));
        }
        set_current_profile(dev, index)?;
        Some(old_index)
    } else {
        None
    };
    let res = f(dev);
    if let Some(index) = old_profile_index {
        if let Err(restore_err) = set_current_profile(dev, index) {
            if res.is_ok() {
                return Err(restore_err);
            }
            tracing::warn!(%restore_err, index, "failed to restore previous profile");
        }
    }
    res
}

fn open_device(args: &ConnectionArgs) -> anyhow::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&args.device)
        .with_context(|| format!("failed to open device {}", args.device.display()))?;
    verify_device_file(&file, &args.device)?;
    Ok(file)
}

fn verify_device_file(file: &File, path: &Path) -> anyhow::Result<()> {
    #[cfg(unix)]
    {
        let metadata = file
            .metadata()
            .with_context(|| format!("failed to stat device {}", path.display()))?;
        anyhow::ensure!(
            metadata.file_type().is_char_device(),
            "device {} is not a character device",
            path.display()
        );

        #[cfg(target_os = "linux")]
        {
            let (major, minor) = linux_major_minor(metadata.rdev());
            let sys_dir = PathBuf::from(format!("/sys/dev/char/{major}:{minor}"));
            if sys_dir.exists() {
                let subsystem = fs::read_link(sys_dir.join("subsystem")).with_context(|| {
                    format!("failed to inspect sysfs subsystem for {}", path.display())
                })?;
                anyhow::ensure!(
                    subsystem.file_name() == Some(OsStr::new("hidraw")),
                    "device {} is not a hidraw device",
                    path.display()
                );
                let uevent_path = sys_dir.join("device/uevent");
                let uevent = fs::read_to_string(&uevent_path).with_context(|| {
                    format!(
                        "failed to read {} for {}",
                        uevent_path.display(),
                        path.display()
                    )
                })?;
                validate_hidraw_uevent(&uevent).with_context(|| {
                    format!(
                        "refusing to communicate with non-HHKB-Studio device {}",
                        path.display()
                    )
                })?;
            }
        }
    }
    #[cfg(not(unix))]
    let _ = (file, path);
    Ok(())
}

#[cfg(any(target_os = "linux", test))]
fn linux_major_minor(rdev: u64) -> (u64, u64) {
    let major = ((rdev >> 8) & 0xfff) | ((rdev >> 32) & 0xffff_f000);
    let minor = (rdev & 0xff) | ((rdev >> 12) & 0xffff_ff00);
    (major, minor)
}

#[cfg(any(target_os = "linux", test))]
fn validate_hidraw_uevent(uevent: &str) -> anyhow::Result<()> {
    let mut hid_id = None;
    let mut hid_name = None;
    for line in uevent.lines() {
        if let Some(value) = line.strip_prefix("HID_ID=") {
            hid_id = Some(value);
        } else if let Some(value) = line.strip_prefix("HID_NAME=") {
            hid_name = Some(value);
        }
    }

    let hid_id = hid_id.ok_or_else(|| anyhow::anyhow!("missing HID_ID in sysfs uevent"))?;
    let vendor_str = hid_id
        .split(':')
        .nth(1)
        .ok_or_else(|| anyhow::anyhow!("malformed HID_ID: {:?}", hid_id))?;
    let vendor_id = u32::from_str_radix(vendor_str, 16)
        .with_context(|| format!("invalid vendor ID in HID_ID: {:?}", hid_id))?;
    anyhow::ensure!(
        vendor_id == u32::from(PFU_VENDOR_ID),
        "unexpected HID vendor ID 0x{vendor_id:04x} (expected PFU 0x{PFU_VENDOR_ID:04x}, HID_NAME={:?})",
        hid_name.unwrap_or("")
    );

    let hid_name = hid_name.ok_or_else(|| anyhow::anyhow!("missing HID_NAME in sysfs uevent"))?;
    anyhow::ensure!(
        hid_name.contains(HHKB_STUDIO_NAME_PREFIX),
        "unexpected HID_NAME {:?} (expected to contain {:?})",
        hid_name,
        HHKB_STUDIO_NAME_PREFIX
    );

    Ok(())
}

fn verify_product_name<D: Read + Write>(dev: &mut D) -> anyhow::Result<()> {
    let message = get_simple(dev, GET_PRODUCT_NAME)?;
    let product_name = truncate_nul_str(&message[3..]);
    anyhow::ensure!(
        product_name.starts_with(HHKB_STUDIO_NAME_PREFIX.as_bytes()),
        "unexpected device product name: {:?}",
        product_name
    );
    Ok(())
}

#[tracing::instrument(skip(dev))]
fn get_simple<D: Read + Write>(dev: &mut D, command: u16) -> io::Result<[u8; 32]> {
    let mut message = [0; 32];
    message[0] = 0x02;
    message[1..3].copy_from_slice(&command.to_be_bytes());
    tracing::trace!(?message, "write");
    dev.write_all(&message)?;
    dev.read_exact(&mut message)?;
    tracing::trace!(?message, "read");
    Ok(message)
}

#[tracing::instrument(skip(dev))]
fn get_current_profile<D: Read + Write>(dev: &mut D) -> io::Result<u16> {
    let message = get_simple(dev, GET_CURRENT_PROFILE)?;
    Ok(u16::from_be_bytes(message[3..5].try_into().unwrap()))
}

#[tracing::instrument(skip(dev))]
fn set_current_profile<D: Read + Write>(dev: &mut D, id: u16) -> io::Result<()> {
    let mut message = [0; 32];
    message[0] = 0x03;
    message[1..3].copy_from_slice(&SET_CURRENT_PROFILE.to_be_bytes());
    message[3..5].copy_from_slice(&id.to_be_bytes());
    tracing::trace!(?message, "write");
    dev.write_all(&message)?;
    // TODO: process response
    dev.read_exact(&mut message)?;
    tracing::trace!(?message, "read");
    dev.read_exact(&mut message)?;
    tracing::trace!(?message, "read");
    Ok(())
}

const MAX_DATA_CHUNK_LEN: u16 = 26; // or 28?

// TODO: Is this a generic function or specific to the profile data?
#[tracing::instrument(skip(dev))]
fn read_data<D: Read + Write>(dev: &mut D, start: u16, len: u16) -> io::Result<Vec<u8>> {
    if len > 0 && start.checked_add(len - 1).is_none() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "read range overflows u16 address space",
        ));
    }
    let mut data = Vec::with_capacity(len.into());
    for offset in (0..len).step_by(MAX_DATA_CHUNK_LEN.into()) {
        let addr = start.checked_add(offset).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "read offset overflows u16 address space",
            )
        })?;
        let n: u8 = cmp::min(MAX_DATA_CHUNK_LEN, len - offset)
            .try_into()
            .unwrap();
        let mut message = [0; 32];
        message[0] = 0x12;
        message[1..3].copy_from_slice(&addr.to_be_bytes());
        message[3] = n;
        tracing::trace!(?message, "write");
        dev.write_all(&message)?;
        dev.read_exact(&mut message)?;
        tracing::trace!(?message, "read");
        data.extend_from_slice(&message[4..][..n.into()]);
    }
    Ok(data)
}

// TODO: Is this a generic function or specific to the profile data?
#[tracing::instrument(skip(dev, data))]
fn write_data<D: Read + Write>(dev: &mut D, start: u16, data: &[u8]) -> io::Result<()> {
    if !data.is_empty() {
        let last_offset = u16::try_from(data.len() - 1).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "write length exceeds u16 address space",
            )
        })?;
        if start.checked_add(last_offset).is_none() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "write range overflows u16 address space",
            ));
        }
    }
    for (i, chunk) in data.chunks(MAX_DATA_CHUNK_LEN.into()).enumerate() {
        let offset = u16::try_from(i)
            .ok()
            .and_then(|idx| MAX_DATA_CHUNK_LEN.checked_mul(idx))
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "write offset overflows u16 address space",
                )
            })?;
        let addr = start.checked_add(offset).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "write address overflows u16 address space",
            )
        })?;
        let mut message = [0; 32];
        message[0] = 0x13;
        message[1..3].copy_from_slice(&addr.to_be_bytes());
        message[3] = chunk.len().try_into().unwrap();
        message[4..][..chunk.len()].copy_from_slice(chunk);
        tracing::trace!(?message, "write");
        dev.write_all(&message)?;
        dev.read_exact(&mut message)?;
        tracing::trace!(?message, "read");
        // TODO: process response
    }
    Ok(())
}

fn pack_dipsw(data: &[u8]) -> u8 {
    // dip-sw bit per byte (not packed), from MSB for pretty printing
    data.iter().fold(0, |acc, v| (acc << 1) | (v & 1))
}

fn truncate_nul_str(data: &[u8]) -> &BStr {
    if let Some(p) = data.iter().position(|&c| c == b'\0') {
        BStr::new(&data[..p])
    } else {
        BStr::new(data)
    }
}

fn sanitize_device_str(data: &[u8]) -> String {
    let raw = truncate_nul_str(data);
    let mut sanitized = String::with_capacity(raw.len());
    for c in String::from_utf8_lossy(raw.as_ref()).chars() {
        if c.is_control() {
            sanitized.extend(c.escape_default());
        } else {
            sanitized.push(c);
        }
    }
    sanitized
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use super::*;

    struct MockDevice {
        responses: VecDeque<[u8; 32]>,
        written: Vec<[u8; 32]>,
    }

    impl MockDevice {
        fn new(responses: Vec<[u8; 32]>) -> Self {
            Self {
                responses: responses.into(),
                written: Vec::new(),
            }
        }
    }

    impl Read for MockDevice {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let Some(resp) = self.responses.pop_front() else {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "no more mock responses",
                ));
            };
            let n = cmp::min(buf.len(), resp.len());
            buf[..n].copy_from_slice(&resp[..n]);
            Ok(n)
        }
    }

    impl Write for MockDevice {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            let mut packet = [0; 32];
            let n = cmp::min(buf.len(), packet.len());
            packet[..n].copy_from_slice(&buf[..n]);
            self.written.push(packet);
            Ok(n)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn test_linux_major_minor() {
        assert_eq!(linux_major_minor(0x0103), (1, 3));
        assert_eq!(linux_major_minor(0xf002), (240, 2));
        let encoded = ((0x1234_u64 & 0xfff) << 8)
            | ((0x1234_u64 & !0xfff) << 32)
            | (0x12345_u64 & 0xff)
            | ((0x12345_u64 & !0xff) << 12);
        assert_eq!(linux_major_minor(encoded), (0x1234, 0x12345));
    }

    #[test]
    fn test_validate_hidraw_uevent_accepts_hhkb_studio() {
        let bt_uevent = "\
DRIVER=hid-generic
HID_ID=0005:000004FE:00000015
HID_NAME=HHKB-Studio2
";
        assert!(validate_hidraw_uevent(bt_uevent).is_ok());

        let usb_uevent = "\
DRIVER=hid-generic
HID_ID=0003:000004FE:00000016
HID_NAME=PFU Limited HHKB-Studio
";
        assert!(validate_hidraw_uevent(usb_uevent).is_ok());
    }

    #[test]
    fn test_validate_hidraw_uevent_rejects_other_devices() {
        let touchpad_uevent = "\
DRIVER=hid-multitouch
HID_ID=0018:000006CB:000076AF
HID_NAME=DELL08AF:00 06CB:76AF Touchpad
";
        assert!(validate_hidraw_uevent(touchpad_uevent).is_err());

        let other_pfu_uevent = "\
DRIVER=hid-generic
HID_ID=0003:000004FE:00000021
HID_NAME=PFU Limited HHKB-Hybrid
";
        assert!(validate_hidraw_uevent(other_pfu_uevent).is_err());
    }

    #[test]
    fn test_verify_product_name() {
        let mut resp = [0; 32];
        resp[3..14].copy_from_slice(b"HHKB-Studio");
        let mut dev = MockDevice::new(vec![resp]);
        assert!(verify_product_name(&mut dev).is_ok());

        let mut bad_resp = [0; 32];
        bad_resp[3..11].copy_from_slice(b"OtherKbd");
        let mut bad_dev = MockDevice::new(vec![bad_resp]);
        assert!(verify_product_name(&mut bad_dev).is_err());
    }

    #[test]
    fn test_maybe_switch_profile_rejects_invalid_old_index() {
        let mut resp = [0; 32];
        resp[3..5].copy_from_slice(&99_u16.to_be_bytes());
        let mut dev = MockDevice::new(vec![resp]);
        let err = maybe_switch_profile(&mut dev, Some(1), |_| Ok(())).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert_eq!(dev.written.len(), 1); // only get_current_profile, no set
    }

    #[test]
    fn test_maybe_switch_profile_preserves_primary_error() {
        let mut current_resp = [0; 32];
        current_resp[3..5].copy_from_slice(&0_u16.to_be_bytes());
        // Enough responses for get_current_profile (1) and initial set_current_profile (2),
        // but NOT for restore set_current_profile so restore fails with UnexpectedEof.
        let mut dev = MockDevice::new(vec![current_resp, [0; 32], [0; 32]]);
        let err = maybe_switch_profile(&mut dev, Some(2), |_| {
            Err::<(), _>(io::Error::new(io::ErrorKind::Other, "primary failure"))
        })
        .unwrap_err();
        assert_eq!(err.to_string(), "primary failure");
    }

    #[test]
    fn test_sanitize_device_str() {
        assert_eq!(sanitize_device_str(b"HHKB-Studio\0extra"), "HHKB-Studio");
        assert_eq!(
            sanitize_device_str(b"HHKB\x1b[31mRed\r\n\0"),
            r"HHKB\u{1b}[31mRed\r\n"
        );
        // C1 control CSI (U+009B) is also escaped.
        assert_eq!(
            sanitize_device_str("HHKB\u{009b}2J".as_bytes()),
            r"HHKB\u{9b}2J"
        );
    }

    #[test]
    fn test_read_bounded() {
        let exact = vec![b'a'; 16];
        assert_eq!(read_bounded(io::Cursor::new(&exact), 16).unwrap(), exact);

        let oversized = vec![b'a'; 17];
        assert!(read_bounded(io::Cursor::new(&oversized), 16).is_err());
    }

    #[test]
    fn test_read_write_data_rejects_u16_overflow() {
        let mut dev = MockDevice::new(vec![]);
        let err = read_data(&mut dev, u16::MAX, 2).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(dev.written.is_empty());

        let err = write_data(&mut dev, u16::MAX, &[1, 2]).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(dev.written.is_empty());
    }
}
