//! The panel's hidraw node: found by USB ID, written one report at a time.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use crate::packet::PACKET_LEN;
use crate::sysfs::{natural_cmp, read_attr};

pub const HIDRAW_ROOT: &str = "/sys/class/hidraw";
pub const DEV_ROOT: &str = "/dev";

const BUS_USB: u32 = 0x0003;
const VENDOR_ID: u32 = 0x2022;
const PRODUCT_ID: u32 = 0x0522;

/// The interrupt OUT report size the descriptor declares.
const REPORT_SIZE: usize = 64;

/// Owns the open device and reopens it after an unplug. `W` is a `File` in
/// the daemon; tests substitute a fake writer.
pub struct Panel<W: Write = File> {
    sys_root: PathBuf,
    dev_root: PathBuf,
    opener: fn(&Path) -> io::Result<W>,
    open: Option<(W, PathBuf)>,
    /// Some firmware rejects anything shorter than the declared 64-byte
    /// report. Once that happens, every later write is padded, across reopens.
    pad: bool,
}

impl Panel<File> {
    /// `sys_root` is normally /sys/class/hidraw and `dev_root` /dev.
    pub fn new(sys_root: impl Into<PathBuf>, dev_root: impl Into<PathBuf>) -> Self {
        Panel::with_opener(sys_root, dev_root, open_write_only)
    }
}

impl<W: Write> Panel<W> {
    fn with_opener(
        sys_root: impl Into<PathBuf>,
        dev_root: impl Into<PathBuf>,
        opener: fn(&Path) -> io::Result<W>,
    ) -> Self {
        Panel {
            sys_root: sys_root.into(),
            dev_root: dev_root.into(),
            opener,
            open: None,
            pad: false,
        }
    }

    /// The node currently open, if any.
    pub fn device(&self) -> Option<&Path> {
        self.open.as_ref().map(|(_, path)| path.as_path())
    }

    /// Sends one packet, finding and opening the device first if needed.
    ///
    /// A failed write closes the device, and the next call runs discovery
    /// again rather than reusing the path: after a replug the panel can come
    /// back as a different /dev/hidrawN, and the old number may now belong to
    /// another device.
    pub fn send(&mut self, packet: &[u8; PACKET_LEN]) -> io::Result<()> {
        if self.open.is_none() {
            self.open = Some(self.open_device()?);
        }
        let (file, path) = self.open.as_mut().expect("opened above");
        let result = send_report(file, packet, &mut self.pad)
            .map_err(|e| io::Error::new(e.kind(), format!("write {}: {e}", path.display())));
        if result.is_err() {
            self.open = None; // dropping the File closes the descriptor
        }
        result
    }

    fn open_device(&self) -> io::Result<(W, PathBuf)> {
        let path = find_hidraw(&self.sys_root, &self.dev_root).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!(
                    "no USB device {VENDOR_ID:04x}:{PRODUCT_ID:04x} under {}",
                    self.sys_root.display()
                ),
            )
        })?;
        let w = (self.opener)(&path)
            .map_err(|e| io::Error::new(e.kind(), format!("open {}: {e}", path.display())))?;
        Ok((w, path))
    }
}

/// Write-only: nothing is ever read, and a read would block on the IN
/// endpoint. Not File::create either, which would make a regular file at the
/// path if the node vanished between discovery and open; every later write
/// would then succeed into it and the panel would silently stop updating.
fn open_write_only(path: &Path) -> io::Result<File> {
    OpenOptions::new().write(true).open(path)
}

/// The panel's node under `dev_root`, matched by USB ID rather than by number
/// because /dev/hidrawN is assigned in enumeration order and moves. If there
/// are several, the lowest-numbered wins.
fn find_hidraw(sys_root: &Path, dev_root: &Path) -> Option<PathBuf> {
    let mut names: Vec<String> = fs::read_dir(sys_root)
        .ok()?
        .flatten()
        .filter(|e| read_attr(&e.path().join("device/uevent")).is_ok_and(|u| is_panel(&u)))
        .filter_map(|e| e.file_name().into_string().ok())
        .collect();
    names.sort_by(|a, b| natural_cmp(a, b));
    names.first().map(|name| dev_root.join(name))
}

/// True if a HID device's uevent has `HID_ID=0003:00002022:00000522`. The
/// fields are bus, vendor and product in hex, zero-padded to eight digits.
fn is_panel(uevent: &str) -> bool {
    uevent
        .lines()
        .filter_map(|line| line.strip_prefix("HID_ID="))
        .any(|id| {
            let fields: Vec<Option<u32>> = id
                .split(':')
                .map(|f| u32::from_str_radix(f, 16).ok())
                .collect();
            fields == [Some(BUS_USB), Some(VENDOR_ID), Some(PRODUCT_ID)]
        })
}

/// Writes one report. If the firmware rejects the short form, switches to the
/// full 64-byte report for this write and every later one.
fn send_report<W: Write>(w: &mut W, packet: &[u8; PACKET_LEN], pad: &mut bool) -> io::Result<()> {
    match write_report(w, packet, *pad) {
        Err(e) if !*pad && is_length_rejection(&e) => {
            *pad = true;
            write_report(w, packet, true)
        }
        other => other,
    }
}

fn is_length_rejection(e: &io::Error) -> bool {
    matches!(e.raw_os_error(), Some(libc::EINVAL | libc::EMSGSIZE))
}

/// One report in exactly one write(). hidraw turns each write() into one
/// report, so the report-ID byte and the packet must travel together, and a
/// short write cannot be completed by a second call.
fn write_report<W: Write>(w: &mut W, packet: &[u8; PACKET_LEN], pad: bool) -> io::Result<()> {
    // buf[0] is the report ID. This descriptor declares none, so it must be 0
    // and the kernel strips it before the report goes out.
    let mut buf = [0u8; 1 + REPORT_SIZE];
    buf[1..=PACKET_LEN].copy_from_slice(packet);
    let len = if pad { buf.len() } else { 1 + PACKET_LEN };
    loop {
        match w.write(&buf[..len]) {
            Ok(n) if n == len => return Ok(()),
            Ok(n) => {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    format!("short write: {n} of {len} bytes"),
                ));
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::packet::build_packet;
    use crate::testutil::{PANEL_UEVENT, TempTree};
    use std::cell::{Cell, RefCell};

    const KEYBOARD_UEVENT: &str = "DRIVER=hid-generic\nHID_ID=0003:0000046D:0000C33F\n";

    fn sent(packet: &[u8; PACKET_LEN]) -> Vec<u8> {
        let mut v = vec![0u8];
        v.extend_from_slice(packet);
        v
    }

    #[test]
    fn is_panel_matches_the_id_fields_exactly() {
        assert!(is_panel(PANEL_UEVENT));
        assert!(is_panel("HID_ID=0003:00002022:00000522"));
        assert!(!is_panel(KEYBOARD_UEVENT));
        assert!(!is_panel("HID_ID=0003:00002022:00000523"));
        assert!(!is_panel("HID_ID=0005:00002022:00000522"), "bluetooth bus");
        assert!(!is_panel("HID_ID=0003:00002022:00000522:00"));
        assert!(!is_panel(
            "HID_NAME=0003:00002022:00000522\nHID_ID=0003:0000046D:0000C33F"
        ));
        assert!(!is_panel(""));
    }

    #[test]
    fn finds_lowest_numbered_panel_among_other_devices() {
        let t = TempTree::new();
        t.hidraw("hidraw0", KEYBOARD_UEVENT);
        t.hidraw("hidraw10", PANEL_UEVENT);
        t.hidraw("hidraw2", PANEL_UEVENT);
        assert_eq!(
            find_hidraw(&t.path("class"), &t.path("dev")),
            Some(t.path("dev/hidraw2"))
        );
    }

    #[test]
    fn absent_panel_is_none() {
        let t = TempTree::new();
        t.hidraw("hidraw0", KEYBOARD_UEVENT);
        assert_eq!(find_hidraw(&t.path("class"), &t.path("dev")), None);
        assert_eq!(find_hidraw(&t.path("nope"), &t.path("dev")), None);
    }

    #[test]
    fn sends_thirteen_bytes_in_one_write() {
        let t = TempTree::new();
        t.hidraw("hidraw1", PANEL_UEVENT);
        t.write("dev/hidraw1", ""); // a regular file stands in for the node

        let mut panel = Panel::new(t.path("class"), t.path("dev"));
        let packet = build_packet(Some(44.3), Some(42.0));
        panel.send(&packet).unwrap();
        assert_eq!(panel.device(), Some(t.path("dev/hidraw1").as_path()));
        assert_eq!(fs::read(t.path("dev/hidraw1")).unwrap(), sent(&packet));
    }

    #[test]
    fn never_creates_the_node() {
        let t = TempTree::new();
        t.hidraw("hidraw1", PANEL_UEVENT);
        t.mkdir("dev"); // /dev exists, only the node is missing

        let mut panel = Panel::new(t.path("class"), t.path("dev"));
        let err = panel.send(&build_packet(None, None)).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
        assert!(err.to_string().contains("hidraw1"), "{err}");
        assert!(!t.path("dev/hidraw1").exists());
        assert_eq!(panel.device(), None);
    }

    #[test]
    fn rediscovers_after_unplug_and_replug_under_a_new_number() {
        if !Path::new("/dev/full").exists() {
            eprintln!("skipping: no /dev/full to make writes fail");
            return;
        }
        let t = TempTree::new();
        let packet = build_packet(Some(50.0), None);
        let mut panel = Panel::new(t.path("class"), t.path("dev"));

        // Not plugged in yet.
        let err = panel.send(&packet).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
        assert!(err.to_string().contains("2022:0522"), "{err}");

        // Plugged in, but every write fails (ENOSPC from /dev/full).
        t.hidraw("hidraw3", PANEL_UEVENT);
        t.mkdir("dev");
        std::os::unix::fs::symlink("/dev/full", t.path("dev/hidraw3")).unwrap();
        let err = panel.send(&packet).unwrap_err();
        assert!(err.to_string().starts_with("write "), "{err}");
        assert_eq!(panel.device(), None, "a failed write closes the device");

        // Replugged as hidraw7: discovery runs again and finds the new node.
        t.remove("class/hidraw3");
        t.hidraw("hidraw7", PANEL_UEVENT);
        t.write("dev/hidraw7", "");
        panel.send(&packet).unwrap();
        assert_eq!(panel.device(), Some(t.path("dev/hidraw7").as_path()));
        assert_eq!(fs::read(t.path("dev/hidraw7")).unwrap(), sent(&packet));
    }

    /// A writer that records every write and answers with `reply(len)`.
    struct Recorder<F: FnMut(usize) -> io::Result<usize>> {
        writes: Vec<Vec<u8>>,
        reply: F,
    }

    impl<F: FnMut(usize) -> io::Result<usize>> Write for Recorder<F> {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.writes.push(buf.to_vec());
            (self.reply)(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn recorder<F: FnMut(usize) -> io::Result<usize>>(reply: F) -> Recorder<F> {
        Recorder {
            writes: Vec::new(),
            reply,
        }
    }

    #[test]
    fn pads_to_64_bytes_once_firmware_rejects_short_report() {
        for errno in [libc::EINVAL, libc::EMSGSIZE] {
            let mut w = recorder(|len| {
                if len < 1 + REPORT_SIZE {
                    Err(io::Error::from_raw_os_error(errno))
                } else {
                    Ok(len)
                }
            });
            let mut pad = false;
            let packet = build_packet(Some(44.3), Some(42.0));
            send_report(&mut w, &packet, &mut pad).unwrap();
            send_report(&mut w, &packet, &mut pad).unwrap();

            assert!(pad, "padding latches on");
            let lens: Vec<usize> = w.writes.iter().map(Vec::len).collect();
            assert_eq!(
                lens,
                [13, 65, 65],
                "errno {errno}: retry padded, then stay padded"
            );
            assert_eq!(w.writes[1][..13], sent(&packet)[..]);
            assert!(w.writes[1][13..].iter().all(|&b| b == 0));
        }
    }

    #[test]
    fn other_errors_are_not_retried_padded() {
        let mut w = recorder(|_| Err(io::Error::from_raw_os_error(libc::EIO)));
        let mut pad = false;
        let err = send_report(&mut w, &build_packet(None, None), &mut pad).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EIO));
        assert!(!pad);
        assert_eq!(w.writes.len(), 1);
    }

    #[test]
    fn short_write_is_an_error_not_a_second_report() {
        let mut w = recorder(|len| Ok(len - 1));
        let mut pad = false;
        let err = send_report(&mut w, &build_packet(None, None), &mut pad).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::WriteZero);
        assert_eq!(w.writes.len(), 1);
    }

    #[test]
    fn interrupted_write_is_retried() {
        let mut calls = 0;
        let mut w = recorder(move |len| {
            calls += 1;
            if calls == 1 {
                Err(io::Error::from(io::ErrorKind::Interrupted))
            } else {
                Ok(len)
            }
        });
        let mut pad = false;
        send_report(&mut w, &build_packet(None, None), &mut pad).unwrap();
        assert_eq!(w.writes.len(), 2);
    }

    thread_local! {
        static LENGTHS: RefCell<Vec<usize>> = const { RefCell::new(Vec::new()) };
        static FAIL_NEXT: Cell<bool> = const { Cell::new(false) };
    }

    /// Firmware that rejects short reports with EINVAL, and fails one write
    /// with EIO when FAIL_NEXT is set (an unplug).
    struct StrictFirmware;

    impl Write for StrictFirmware {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            LENGTHS.with(|l| l.borrow_mut().push(buf.len()));
            if FAIL_NEXT.replace(false) {
                Err(io::Error::from_raw_os_error(libc::EIO))
            } else if buf.len() < 1 + REPORT_SIZE {
                Err(io::Error::from_raw_os_error(libc::EINVAL))
            } else {
                Ok(buf.len())
            }
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn panel_stays_padded_across_sends_and_reopens() {
        let t = TempTree::new();
        t.hidraw("hidraw1", PANEL_UEVENT);
        let mut panel = Panel::with_opener(t.path("class"), t.path("dev"), |_| Ok(StrictFirmware));
        let packet = build_packet(Some(44.3), Some(42.0));

        panel.send(&packet).unwrap(); // 13 rejected, retried as 65
        panel.send(&packet).unwrap(); // 65 straight away
        FAIL_NEXT.set(true);
        panel.send(&packet).unwrap_err(); // EIO closes the device
        assert_eq!(panel.device(), None);
        panel.send(&packet).unwrap(); // reopened, still padded

        assert_eq!(LENGTHS.take(), [13, 65, 65, 65, 65]);
    }
}
